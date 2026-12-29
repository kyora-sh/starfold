// Owns the WebSocket and decodes the video. Complete frames go to the page's <video>
// stripes (MediaStreamTrackGenerator, where the browser has it), or are painted straight
// onto its OffscreenCanvas the moment they are complete; dav1d-wasm pictures always are.
//
// A protocol 2 server offers codecs in its hello: the worker tests each offered
// decoder configuration, tells the server which it decodes, and configures its
// decoders from the server's `codec` message of each epoch. An older server gets
// protocol 1: H.264, configured from each keyframe's SPS.
//
// Decoders are WebCodecs, or dav1d-wasm for AV1 when WebCodecs decodes no offer (Safari
// and iOS without AV1 hardware, for one); dav1d.js and dav1d.wasm are fetched only then.
//
// On a protocol 2 server, a browser whose WebTransport can pin a certificate hash asks for
// its video and audio on QUIC (quic.ts). Until the server's notice of the switch, or a
// picture on QUIC that overtakes it, the media stays on the socket and what QUIC brings is
// held; after a failed try, or the notice that media is back on the socket, it asks again on
// the same socket after a pause.
import { FrameQueue, KeyRequests, Percentiles } from './assembly';
import type { Part } from './assembly';
import { avcCodec, familyOf, keyframeCodec } from './codecs';
import type { Dav1d, Dav1dBundle, Picture, StripeDecoder } from './decoders';
import { WebCodecsDecoder } from './decoders';
import { FRAMED_SEND_LIMIT, frameBinary, frameText, unframe } from './frame';
import { NO_COMMON_CODEC, PROTOCOL_ERROR } from './embed/types';
import { InputPath } from './input';
import { serveLife } from './life';
import type { LifeUp } from './life';
import { Link } from './link';
import type { LinkMode } from './link';
import { FellBehind, StreamRate } from './pace';
import { configKey, dav1dDecodes, decoderConfig, probe } from './probe';
import type { Accepted } from './probe';
import { canPin, QuicMedia, QuicPauses } from './quic';
import type { QuicOffer } from './quic';
import {
	Bin,
	cmd,
	isCurrent,
	isEarly,
	msg,
	parseVideoHeader,
	VIDEO_HEADER_BYTES,
	VIDEO_V2_HEADER_BYTES,
} from './protocol';
import type {
	CodecMessage,
	StripeFrame,
	FromWorker,
	Hello,
	Implementation,
	PcmChunk,
	ServerMessage,
	Stats,
	Stripe,
	ToWorker,
	VideoOffer,
} from './protocol';

declare const self: DedicatedWorkerGlobalScope & {
	starfoldDav1d?: Dav1dBundle;
};

/** The page's query, handed on in the fragment: the worker's own query names its version. */
const query = new URLSearchParams(self.location.hash.slice(1));
const noDraw = query.has('nodraw');
/** Test hook: act as a browser with no hardware WebCodecs decoder and no WebCodecs AV1. */
const noHardware = query.has('nohwdecode');
/** Frames waiting for their stripes before the decoders are taken as stuck. */
const MAX_PENDING = 32;

let presentToMain = false;
let surface: 'video' | 'canvas' | null = null;
let painted = false;
let ws: WebSocket | null = null;
let url = '';
let framed = false;
let link: Link | null = null;
let canvas: OffscreenCanvas | null = null;
let ctx: OffscreenCanvasRenderingContext2D | null = null;
let audioDecoder: AudioDecoder | null = null;
let audioPort: MessagePort | null = null;
let audioTs = 0;
let wantVideo = true;
let wantAudio = false;
/** 0 until the server's hello says which protocol it speaks. */
let proto = 0;
/** `v,` waits for the capability hello, so the server doesn't take this for an old client. */
let videoSent = false;
let helloSeq = 0;
/** Whether this socket asked for media on QUIC. */
let quicAsked = false;
let quic: QuicMedia | null = null;
/** Where this socket's video and audio are taken from. */
let mediaOn: 'ws' | 'quic' = 'ws';
/** Whether the server's notice of the switch to this QUIC session has come. */
let quicNoticed = false;
/** What QUIC brought before the switch. */
let quicHeld: ArrayBuffer[] = [];
/** When the media last moved to QUIC. */
let quicSince = 0;
let quicPauses = new QuicPauses();
let quicTimer: ReturnType<typeof setTimeout> | undefined;

// Firefox throws if getContext('2d') is called twice on one canvas; reuse it.
// Fall back to default attrs if the ones below are rejected.
function get2dContext(
	c: OffscreenCanvas
): OffscreenCanvasRenderingContext2D | null {
	if (ctx) return ctx;
	try {
		return c.getContext('2d', { alpha: false, desynchronized: true });
	} catch {
		try {
			return c.getContext('2d');
		} catch {
			post({ t: 'log', s: 'no video: the canvas has no 2d context' });
			return null;
		}
	}
}
/** One per socket: async work started on an earlier connection is dropped. */
let conn = 0;
/** When the current socket opened (null until it does): the page's reconnect times it so. */
let openedAt: number | null = null;
/** Protocol 2: the epoch announced last, and whether the decoders are set up for it. */
let epoch = 0;
let ready = false;
/** Protocol 2: the decoders for this epoch are being set up, and the pictures that came before. */
let settingUp = false;
let early: Uint8Array[] = [];
/** Protocol 2: each stripe's decoder in this epoch. */
let plans: StripePlan[] = [];
/** Protocol 2: the server's encoder in this epoch. */
let encoder: string | null = null;
/** How each tested configuration decodes here. */
const accepted = new Map<string, Accepted>();
/** Decoder errors in this epoch; a codec that keeps failing is reported. */
let errors: number[] = [];
let dav1d: Dav1d | null = null;
let dav1dLoad: Promise<Dav1d | null> | null = null;

interface StripePlan {
	implementation: Implementation;
	config: VideoDecoderConfig;
	hardwareAcceleration?: HardwareAcceleration;
}

// The screen arrives as independent stripes, one decoder each.
interface StripeState {
	dec: StripeDecoder | null;
	codec: string | null;
	waitingKey: boolean;
	ts: number;
	/** Decoder timestamp -> frame id. */
	ids: Map<number, number>;
}
/** The display's refresh rate the page measured, once it has. */
let hz: number | undefined;
/** A hello went out on this connection before the display rate was known. */
let hzOwed = false;
let rate = new StreamRate();
let behind = new FellBehind();
let layout: Stripe[] = [];
let width = 0;
const stripes: StripeState[] = [];
const frames = new FrameQueue<Picture>(MAX_PENDING);
const keyframes = new KeyRequests(() =>
	send(proto === 2 ? msg.keyframe(epoch) : cmd.keyframe)
);
const input = new InputPath(send);
const times = new Percentiles();
const st = {
	frames: 0,
	bytes: 0,
	decodeMs: 0,
	pipeMs: 0,
	lastReport: performance.now(),
	dropped: 0,
};

const utf8 = new TextEncoder();

/** Framed, a message over `FRAMED_SEND_LIMIT` isn't sent (framing it would fail);
 * unframed, everything is sent as it always was. */
function sendable(n: number): boolean {
	if (!framed || n <= FRAMED_SEND_LIMIT) return true;
	console.warn(`[starfold] not sent: a ${n}-byte message is over the limit`);
	return false;
}

function send(s: string) {
	if (!ws || ws.readyState !== WebSocket.OPEN) return;
	if (framed && !sendable(utf8.encode(s).byteLength)) return;
	ws.send(framed ? frameText(s) : s);
}
function post(m: FromWorker, transfer: Transferable[] = []) {
	self.postMessage(m, transfer);
}

/** Embedded: the page's lifecycle port (life.ts); nothing from the server is posted on it. */
let life: MessagePort | null = null;
function up(m: LifeUp) {
	life?.postMessage(m, []);
}

/**
 * Something the server sent could not be handled. Embedded, the attempt ends: the socket is
 * closed and the page hears PROTOCOL_ERROR. The served page goes on as before (the error is
 * thrown and the stream carries on).
 */
function protocolFailure(e: unknown) {
	if (!life) throw e;
	link?.abort(PROTOCOL_ERROR.code, PROTOCOL_ERROR.reason);
}

/** protocolFailure for work started on connection `c`: once a newer socket exists, it is dropped. */
const failureOf = (c: number) => (e: unknown) => {
	if (life && c !== conn) return;
	protocolFailure(e);
};

function makeLink(mode: LinkMode) {
	return new Link(url, mode, {
		opening(sock) {
			ws = sock;
			conn++;
			mediaOnWs();
			input.reset();
			quicAsked = false;
			quicPauses = new QuicPauses();
			rate = new StreamRate();
			behind = new FellBehind();
			hzOwed = false;
			openedAt = null;
		},
		open(id) {
			openedAt = performance.now();
			if (life) up({ t: 'open', id });
			else post({ t: 'status', s: 'open' });
			send(cmd.audio(wantAudio));
		},
		closed(id, code, reason) {
			const openMs = openedAt === null ? null : performance.now() - openedAt;
			openedAt = null;
			if (life) up({ t: 'closed', id, code, reason, openMs });
			else post({ t: 'status', s: 'closed' });
			proto = 0;
			videoSent = false;
			mediaOnWs();
			epoch = 0;
			ready = false;
			settingUp = false;
			early = [];
			encoder = null;
			resetDecoder();
		},
		askPreamble(id) {
			up({ t: 'preamble', id });
		},
		connectFailed(id) {
			up({ t: 'connectFailed', id });
		},
		message(data) {
			let m = data;
			if (framed) {
				try {
					if (typeof data === 'string') throw new TypeError('a text message');
					const f = unframe(data);
					m = f.t === 'text' ? f.s : f.b;
				} catch (err) {
					post({ t: 'log', s: `framed socket: ${err}` });
					ws?.close(4003, 'not a framed message');
					return;
				}
			}
			if (mediaOn === 'quic' && typeof m !== 'string' && isMedia(m)) return;
			try {
				onMessage(m);
			} catch (e) {
				protocolFailure(e);
			}
		},
	});
}

function isMedia(m: ArrayBuffer) {
	const kind = new Uint8Array(m)[0];
	return kind === Bin.Video || kind === Bin.VideoV2 || kind === Bin.Audio;
}

function onMessage(data: string | ArrayBuffer) {
	if (typeof data === 'string') return onText(data);
	const b = new Uint8Array(data);
	switch (b[0]) {
		case Bin.Video:
		case Bin.VideoV2:
			onVideo(b);
			break;
		case Bin.Audio:
			onAudio(b);
			break;
		case Bin.Cursor:
			post({ t: 'cursor', buf: data }, [data]);
			break;
		case Bin.ClipImage:
			post({ t: 'clipImage', buf: data }, [data]);
			break;
	}
}

function onText(s: string) {
	let m: ServerMessage;
	try {
		m = JSON.parse(s);
	} catch {
		return;
	}
	if (m.t === 'ping') {
		send(cmd.pong(m.s));
		return;
	}
	if (m.t === 'close') {
		try {
			ws?.close();
		} catch {}
		return;
	}
	if (m.t === 'codec') {
		onCodec(m);
		return;
	}
	if (m.t === 'media-offer') {
		if (quicAsked && !quic && m.quic && m.token && m.cert)
			onQuicOffer(m as QuicOffer);
		return;
	}
	if (m.t === 'media') {
		if (m.on === 'quic' && quic) {
			quicNoticed = true;
			if (mediaOn !== 'quic') mediaOnQuic();
		} else if (quicNoticed) {
			early = [];
			frames.cut();
			quicAgain(performance.now() - quicSince);
		}
		return;
	}
	if (m.t === 'hello') {
		onHello(m);
		return post({ ...m, conn });
	}
	post(m);
}

/** Media on QUIC from here on: what it brought so far counts, what the socket brings is older. */
function mediaOnQuic() {
	mediaOn = 'quic';
	quicSince = performance.now();
	const held = quicHeld;
	quicHeld = [];
	for (const b of held) onMessage(b);
}

/**
 * Whether `m` from QUIC is a picture the decoders are set up for. The first one needs nothing
 * the socket still has to deliver: it is a keyframe, or the server knows that all before it
 * were shown. Its notice, sent at the same moment, comes seconds later on a link that loses
 * packets.
 */
function isSwitch(m: Uint8Array) {
	if (m[0] !== Bin.VideoV2) return false;
	const h = parseVideoHeader(m);
	return isCurrent(h, proto, epoch, ready);
}

/** Media back on the socket: a QUIC session is closed and nothing more from it counts. */
function mediaOnWs() {
	clearTimeout(quicTimer);
	input.close();
	quic?.close();
	quic = null;
	quicNoticed = false;
	mediaOn = 'ws';
	quicHeld = [];
}

/** A try for QUIC failed, or a session that carried media ended: the next try after a pause. */
function quicAgain(carriedMs = 0) {
	mediaOnWs();
	quicTimer = setTimeout(
		() => send(cmd.media('quic')),
		quicPauses.next(carriedMs)
	);
}

/**
 * Tries the session `o` offers. The server is told when it ends, also before it brought
 * anything: the server may have moved the media already, with its notice still on the way.
 */
function onQuicOffer(o: QuicOffer) {
	const q = new QuicMedia(WebTransport, () => {
		if (quic !== q) return;
		send(cmd.media('ws'));
		if (mediaOn === 'ws') quicAgain();
	});
	quic = q;
	const c = conn;
	const take = (m: Uint8Array) => {
		if (quic !== q || c !== conn) return;
		const b = m.slice().buffer;
		try {
			if (mediaOn === 'quic') onMessage(b);
			else {
				quicHeld.push(b);
				if (!isSwitch(m)) return;
				frames.cut();
				mediaOnQuic();
			}
		} catch (e) {
			protocolFailure(e);
		}
	};
	void q.open(new URL(url).hostname, o, take).then((ok) => {
		const copies = ok && quic === q && o.input ? q.datagrams() : null;
		if (copies) input.open(copies);
		if (ok || quic !== q) return ok;
		quicAgain();
		post({
			t: 'log',
			s: 'media on quic: no session; it stays on the WebSocket for now',
		});
		return ok;
	});
}

function setLayout(w: number, h: number, list: Stripe[]) {
	if (!canvas) return;
	if (canvas.width !== w || canvas.height !== h) {
		canvas.width = w;
		canvas.height = h;
	}
	ctx = get2dContext(canvas);
	layout = list;
	width = w;
}

function sendVideo() {
	if (videoSent) return;
	videoSent = true;
	send(cmd.video(wantVideo));
}

function onHello(m: Hello) {
	if (m.protocol !== 2 || !Array.isArray(m.videoOffers)) {
		proto = 1;
		if (typeof VideoDecoder === 'undefined')
			post({ t: 'log', s: 'no video: this browser has no WebCodecs' });
		setLayout(m.w, m.h, m.stripes && m.stripes.length ? m.stripes : [[0, m.h]]);
		resetDecoder();
		sendVideo();
		return;
	}
	// Each hello (the first, and one per new screen size) is answered with what decodes
	// at its sizes; the last picture stays up until the server's next `codec`.
	proto = 2;
	answer(conn, ++helloSeq, m.offer, m.videoOffers).catch(failureOf(conn));
	if (!quicAsked && canPin()) {
		quicAsked = true;
		send(cmd.media('quic'));
	}
}

async function supported(c: VideoDecoderConfig): Promise<boolean> {
	if (typeof VideoDecoder === 'undefined') return false;
	try {
		return !!(await VideoDecoder.isConfigSupported(c)).supported;
	} catch {
		return false;
	}
}

function loadDav1d(): Promise<Dav1d | null> {
	dav1dLoad ??= (async () => {
		try {
			importScripts(new URL('dav1d.js', self.location.href).href);
			dav1d = await self.starfoldDav1d!.load(
				new URL('dav1d.wasm', self.location.href).href
			);
			post({ t: 'log', s: `dav1d-wasm ready (${dav1d.renderer})` });
		} catch (e) {
			post({ t: 'log', s: `dav1d-wasm unavailable: ${e}` });
		}
		return dav1d;
	})();
	return dav1dLoad;
}

async function answer(
	c: number,
	seq: number,
	offer: number | undefined,
	offers: VideoOffer[]
) {
	const r = await probe(offers, {
		supported,
		dav1d: async () => !!(await loadDav1d()),
		dav1dDecodes,
		noHardware,
	});
	if (c !== conn || seq !== helloSeq || proto !== 2) return;
	for (const [k, a] of r.accepted) accepted.set(k, a);
	send(msg.hello(offer, r.decode, hz));
	hzOwed = hz === undefined;
	sendVideo();
}

/** A new epoch: everything of the old one is dropped, and once every stripe's
 * decoder configuration checks out the server is told it can send. */
function onCodec(m: CodecMessage) {
	if (proto !== 2 || m.epoch <= epoch) return;
	epoch = m.epoch;
	ready = false;
	settingUp = m.error === undefined;
	early = early.filter((b) =>
		isEarly(parseVideoHeader(b), proto, epoch, settingUp)
	);
	encoder = null;
	errors = [];
	resetDecoder();
	if (m.error !== undefined) {
		if (life) {
			link?.abort(NO_COMMON_CODEC.code, NO_COMMON_CODEC.reason);
			return;
		}
		post({ t: 'log', s: `no video: ${m.error}` });
		post(m);
		return;
	}
	configure(conn, m).catch(failureOf(conn));
}

async function plan(m: Extract<CodecMessage, { w: number }>) {
	return Promise.all(
		m.stripes.map(async (s): Promise<StripePlan | null> => {
			const a = accepted.get(configKey(s.config));
			if (a?.implementation === 'dav1d-wasm')
				return dav1d && m.codec === 'av1' && dav1dDecodes(s.config.codec)
					? {
							implementation: 'dav1d-wasm',
							config: decoderConfig(s.config, 'no-preference'),
						}
					: null;
			const hw = a?.hardwareAcceleration ?? 'no-preference';
			const config = decoderConfig(s.config, hw);
			if (noHardware && m.codec === 'av1') return null;
			return (await supported(config))
				? { implementation: 'webcodecs', config, hardwareAcceleration: hw }
				: null;
		})
	);
}

async function configure(c: number, m: Extract<CodecMessage, { w: number }>) {
	const list = await plan(m);
	if (c !== conn || m.epoch !== epoch) return;
	settingUp = false;
	const held = early;
	early = [];
	if (!list.every((p) => p !== null)) {
		early = held.filter((b) =>
			isEarly(parseVideoHeader(b), proto, epoch, settingUp)
		);
		send(msg.error(m.epoch, 'unsupported'));
		return;
	}
	plans = list as StripePlan[];
	encoder = m.backend ? `${m.backend} (${m.hardware ? 'hw' : 'sw'})` : null;
	setLayout(
		m.w,
		m.h,
		m.stripes.map((s): Stripe => [s.y, s.h])
	);
	ready = true;
	send(msg.ready(m.epoch));
	post(m);
	for (const b of held) onVideo(b);
}

function closeDecoders() {
	for (const sd of stripes) sd.dec?.close();
	stripes.length = 0;
}

function resetDecoder() {
	keyframes.reset();
	frames.reset();
	closeDecoders();
}

/** Drops everything so far and starts again from the next keyframe. Acks are cumulative,
 * so acking the newest frame keeps the dropped ones from holding up flow control. */
function restart() {
	const id = frames.cut();
	closeDecoders();
	if (id !== null) input.ack(proto === 2 ? msg.ack(epoch, id) : cmd.ack(id));
	keyframes.ask();
}

function stripeState(i: number): StripeState {
	return (
		stripes[i] ||
		(stripes[i] = {
			dec: null,
			codec: null,
			waitingKey: true,
			ts: 0,
			ids: new Map(),
		})
	);
}

function onDecodeError(i: number, sd: StripeState, e: number, err: Error) {
	post({ t: 'log', s: `stripe ${i} decoder error: ${err.message}` });
	if (stripes[i] !== sd) return;
	if (proto === 2 && e === epoch && ready) {
		const now = performance.now();
		errors = errors.filter((t) => now - t < 10000);
		errors.push(now);
		if (errors.length >= 3) {
			// It keeps failing here: the server moves on to its next codec.
			ready = false;
			resetDecoder();
			send(msg.error(e, 'decode-error'));
			return;
		}
	}
	restart();
}

function makeDecoder(i: number, p: StripePlan): StripeDecoder {
	const sd = stripeState(i);
	const e = epoch;
	const sink = {
		output: (pic: Picture) => {
			const id = sd.ids.get(pic.timestamp);
			sd.ids.delete(pic.timestamp);
			if (
				stripes[i] !== sd ||
				id === undefined ||
				!frames.add(id, { i, y: layout[i] ? layout[i][0] : 0, pic })
			) {
				pic.close();
				return;
			}
			flush();
		},
		none: (ts: number) => {
			const id = sd.ids.get(ts);
			sd.ids.delete(ts);
			if (stripes[i] !== sd || id === undefined) return;
			frames.skip(id);
			flush();
		},
		error: (err: Error) => onDecodeError(i, sd, e, err),
	};
	if (p.implementation === 'dav1d-wasm') {
		if (!dav1d) throw new Error('dav1d-wasm is not loaded');
		return dav1d.open(sink);
	}
	return new WebCodecsDecoder(p.config, sink);
}

function setSurface(s: 'video' | 'canvas') {
	if (s === surface) return;
	surface = s;
	post({ t: 'surface', s });
}

function present(id: number, parts: Part<Picture>[], t0: number) {
	if (parts.length) keyframes.shown();
	if (presentToMain && parts.length && parts.every((g) => g.pic.take)) {
		setSurface('video');
		const out: StripeFrame[] = parts.map((g) => ({
			i: g.i,
			y: g.y,
			frame: g.pic.take!(
				width || Infinity,
				layout[g.i] ? layout[g.i][1] : Infinity
			),
		}));
		post(
			{ t: 'frames', parts: out },
			out.map((g) => g.frame)
		);
	} else if (parts.length) {
		setSurface('canvas');
		for (const g of parts) {
			const h = layout[g.i] ? layout[g.i][1] : Infinity;
			if (ctx && !noDraw) g.pic.draw(ctx, g.y, width || Infinity, h);
			g.pic.close();
		}
		if (!painted && (ctx || noDraw)) {
			painted = true;
			post({ t: 'painted' });
		}
	}
	input.ack(proto === 2 ? msg.ack(epoch, id) : cmd.ack(id));
	const ms = performance.now() - t0;
	st.frames++;
	st.decodeMs += ms;
	times.add(ms);
}

function flush() {
	frames.flush(present);
}

function dropAll() {
	st.dropped += frames.size;
	restart();
}

/** The stripe's decoder configuration for a keyframe: protocol 2's for this epoch, with
 * the codec string the keyframe's own parameter sets give; protocol 1's from its SPS. */
function keyConfig(i: number, data: Uint8Array): StripePlan {
	if (proto !== 2)
		return {
			implementation: 'webcodecs',
			config: {
				codec: avcCodec(data) || 'avc1.640034',
				optimizeForLatency: true,
				hardwareAcceleration: 'no-preference',
			},
		};
	const p = plans[i];
	const family = familyOf(p.config.codec);
	const actual = family && keyframeCodec(family, data);
	return actual && actual !== p.config.codec
		? { ...p, config: { ...p.config, codec: actual } }
		: p;
}

function onVideo(b: Uint8Array) {
	const h = parseVideoHeader(b);
	if (isEarly(h, proto, epoch, settingUp)) {
		early.push(b);
		return;
	}
	if (!isCurrent(h, proto, epoch, ready) || (proto === 2 && !plans[h.stripe]))
		return;
	if (proto !== 2 && typeof VideoDecoder === 'undefined') return;
	if (!frames.seen(h.frame)) return;
	const v2 = proto === 2;
	const data = b.subarray(v2 ? VIDEO_V2_HEADER_BYTES : VIDEO_HEADER_BYTES);
	st.bytes += b.length;
	const first = !frames.has(h.frame);
	if (!frames.open(h.frame, h.parts, performance.now())) {
		if (behind.note(performance.now())) send(msg.slow());
		dropAll();
		return;
	}
	frames.came(h.frame, h.stripe, h.key, layout.length);
	if (first) {
		st.pipeMs += h.pipe / 10;
		rate.note(performance.now());
	}
	const sd = stripeState(h.stripe);
	if (sd.waitingKey && !h.key) {
		frames.skip(h.frame);
		st.dropped++;
		keyframes.ask();
		flush();
		return;
	}
	if (h.key) {
		const p = keyConfig(h.stripe, data);
		const codec = `${p.implementation}/${p.config.codec}`;
		if (!sd.dec || codec !== sd.codec) {
			sd.dec?.close();
			sd.dec = null;
			sd.codec = codec;
			sd.ids.clear();
			try {
				sd.dec = makeDecoder(h.stripe, p);
			} catch (e) {
				onDecodeError(h.stripe, sd, epoch, new Error(`configure failed: ${e}`));
				return;
			}
		}
		sd.waitingKey = false;
		if (layout.every((_, i) => stripes[i]?.waitingKey === false))
			keyframes.done();
	}
	const dec = sd.dec!;
	if (dec.queued >= rate.maxQueued()) {
		post({ t: 'log', s: `stripe ${h.stripe} decoder fell behind` });
		if (behind.note(performance.now())) send(msg.slow());
		dropAll();
		return;
	}
	const ts = ++sd.ts;
	sd.ids.set(ts, h.frame);
	try {
		dec.decode(data, h.key, ts);
	} catch (e) {
		onDecodeError(h.stripe, sd, epoch, new Error(`decode threw: ${e}`));
	}
}

function onAudio(b: Uint8Array) {
	const port = audioPort;
	if (!port || typeof AudioDecoder === 'undefined') return;
	if (!audioDecoder) {
		audioDecoder = new AudioDecoder({
			output: (ad) => {
				const n = ad.numberOfFrames;
				const chunk: PcmChunk = {
					l: new Float32Array(n),
					r: new Float32Array(n),
				};
				ad.copyTo(chunk.l, { planeIndex: 0, format: 'f32-planar' });
				if (ad.numberOfChannels > 1)
					ad.copyTo(chunk.r, { planeIndex: 1, format: 'f32-planar' });
				else chunk.r.set(chunk.l);
				ad.close();
				port.postMessage(chunk, [chunk.l.buffer, chunk.r.buffer]);
			},
			error: () => {
				audioDecoder = null;
			},
		});
		audioDecoder.configure({
			codec: 'opus',
			sampleRate: 48000,
			numberOfChannels: 2,
		});
	}
	audioTs += 10000;
	try {
		audioDecoder.decode(
			new EncodedAudioChunk({
				type: 'key',
				timestamp: audioTs,
				data: b.subarray(1),
			})
		);
	} catch {}
}

setInterval(() => {
	const now = performance.now();
	const dt = (now - st.lastReport) / 1000;
	const n = st.frames;
	const { p50, p95 } = times.take();
	const s0 = stripes[0];
	const p0 = proto === 2 ? plans[0] : undefined;
	const stats: Stats = {
		t: 'stats',
		fps: n / dt,
		kbps: (st.bytes * 8) / 1000 / dt,
		decodeMs: n ? st.decodeMs / n : 0,
		decodeP50: p50,
		decodeP95: p95,
		pipeMs: n ? st.pipeMs / n : 0,
		codec: s0?.codec ? s0.codec.slice(s0.codec.indexOf('/') + 1) : null,
		encoder,
		implementation: s0?.dec?.implementation ?? null,
		hw:
			s0?.dec?.implementation === 'webcodecs'
				? (p0?.hardwareAcceleration ?? 'no-preference')
				: null,
		stripes: layout.length,
		dropped: st.dropped,
		queue: frames.size,
		media: mediaOn,
	};
	post(stats);
	st.frames = 0;
	st.bytes = 0;
	st.decodeMs = 0;
	st.pipeMs = 0;
	st.lastReport = now;
}, 1000);

self.addEventListener('message', (e: MessageEvent<ToWorker>) => {
	const m = e.data;
	switch (m.t) {
		case 'init':
			canvas = m.canvas;
			url = m.url;
			framed = m.framed === true;
			presentToMain = m.presentToMain;
			ctx = get2dContext(canvas);
			if (m.embed) {
				life = m.embed.life;
				link = makeLink({ embed: true, protocols: m.embed.protocols });
				serveLife(life, link);
			} else {
				link = makeLink({ embed: false });
			}
			link.start();
			break;
		case 'send':
			input.send(m.d);
			break;
		case 'resize':
			if (m.conn === conn && proto !== 0) send(cmd.resize(m.w, m.h));
			break;
		case 'sendBin':
			if (ws && ws.readyState === WebSocket.OPEN && sendable(m.d.byteLength)) {
				ws.send(framed ? frameBinary(m.d) : m.d);
				if (new Uint8Array(m.d)[0] === Bin.ClipImageUp) input.mark();
			}
			break;
		case 'video':
			if (wantVideo !== m.on) {
				wantVideo = m.on;
				if (m.on) {
					resetDecoder();
					// Protocol 2: the server announces a new epoch.
					if (proto === 2) ready = false;
				}
				if (videoSent) send(cmd.video(m.on));
			}
			break;
		case 'hz':
			hz = m.hz;
			if (hzOwed) send(msg.hz(m.hz));
			hzOwed = false;
			break;
		case 'audioPort':
			audioPort = m.port;
			wantAudio = true;
			send(cmd.audio(true));
			break;
	}
});
