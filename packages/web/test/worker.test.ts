// The production worker (src/worker.ts) in a real Worker, driven over its lifecycle port by the
// page's PageLife, against a real WebSocket server: the worker's own close and open posts, its
// handling of what the server sends, and termination with a preamble reply in transit.
import { afterEach, describe, expect, test } from 'bun:test';
import { PageLife } from '../src/embed/attempts';
import type { LifeOptions } from '../src/embed/attempts';
import { NO_COMMON_CODEC, PROTOCOL_ERROR } from '../src/embed/types';
import type { Status } from '../src/embed/types';
import { fakeServer, keyframe, QUIC_PORT, sleep, until } from './server';

const WORKER = new URL('../src/worker.ts', import.meta.url).href;
const PRELOAD = new URL('./worker-preload.ts', import.meta.url).href;
const FLAGGED = new URL('./worker-flagged.ts', import.meta.url).href;
const NO_TIMERS = new URL('./worker-no-timers.ts', import.meta.url).href;
const SLOW_DECODER = new URL('./worker-slow-decoder.ts', import.meta.url).href;
const LATE_DECODER = new URL('./worker-late-decoder.ts', import.meta.url).href;
const FAILING_DECODER = new URL('./worker-failing-decoder.ts', import.meta.url)
	.href;
const QUIC = new URL('./worker-quic.ts', import.meta.url).href;

let cleanup: (() => void)[] = [];
afterEach(() => {
	for (const f of cleanup.toReversed()) f();
	cleanup = [];
});

/** The real worker on the lifecycle port, as mount() starts it, and the page's side. */
function start(
	o: LifeOptions,
	onReplyPosted?: (w: Worker) => void,
	preload: string[] = []
) {
	const s = fakeServer();
	const worker = new Worker(WORKER, {
		preload: [PRELOAD, ...preload],
	} as WorkerOptions);
	const ch = new MessageChannel();
	const seen = {
		status: [] as Status[],
		closes: [] as [number, string][],
	};
	if (onReplyPosted) {
		const post = ch.port1.postMessage.bind(ch.port1);
		ch.port1.postMessage = (m: { t: string }, t?: Transferable[]) => {
			post(m, t ?? []);
			if (m.t === 'preamble') onReplyPosted(worker);
		};
	}
	const page = new PageLife(ch.port1, {
		...o,
		onStatus: (st) => seen.status.push(st),
		onClose: (c, r) => seen.closes.push([c, r]),
	});
	worker.postMessage(
		{
			t: 'init',
			canvas: {},
			url: s.url,
			presentToMain: false,
			embed: { life: ch.port2 },
		},
		[ch.port2]
	);
	cleanup.push(s.stop, () => worker.terminate());
	return { s, page, seen, worker };
}

function video(codec: string, n = 1) {
	const config = { codec, codedWidth: 640, codedHeight: 360 / n };
	const stripes = Array.from({ length: n }, (_, i) => i * (360 / n));
	return {
		codec: 'h264',
		stripes: stripes.map((y) => ({ y, h: 360 / n, config })),
	};
}

/** A worker that has answered an H.264 offer: what it sent, and an epoch's `codec` and keyframe. */
async function agreed(stripes: number, ...preload: string[]) {
	const { s, page, seen, worker } = start(
		{ preamble: () => 'ticket' },
		undefined,
		preload
	);
	page.connect();
	await until(() => !!s.conns[0]?.ws && seen.status.includes('open'), 5000);
	const { ws, got } = s.conns[0] as Required<(typeof s.conns)[0]>;
	const json = () => got.filter((m) => m[0] === '{').map((m) => JSON.parse(m));
	const size = { w: 640, h: 360 };
	const codec = (epoch: number, name = 'avc1.640028') =>
		ws.send(
			JSON.stringify({ t: 'codec', epoch, ...size, ...video(name, stripes) })
		);
	const key = (epoch: number, frame = 9) => ws.send(keyframe(epoch, frame));
	const videoOffers = [video('avc1.640028', stripes)];
	ws.send(JSON.stringify({ t: 'hello', protocol: 2, ...size, videoOffers }));
	await until(() => json().some((m) => m.t === 'hello'), 5000);
	return { json, codec, key, ws, got, worker };
}

/** A worker that asks for its media on QUIC: its requests, and where it says its media is. */
async function asking() {
	const { s, page, seen, worker } = start(
		{ preamble: () => 'ticket' },
		undefined,
		[QUIC]
	);
	let media = '';
	worker.addEventListener('message', (e: MessageEvent) => {
		if (e.data.t === 'stats') media = e.data.media;
	});
	page.connect();
	await until(() => !!s.conns[0]?.ws && seen.status.includes('open'), 5000);
	const { ws, got } = s.conns[0] as Required<(typeof s.conns)[0]>;
	const say = (m: object) => ws.send(JSON.stringify(m));
	say({ t: 'hello', protocol: 2, w: 640, h: 360, videoOffers: [] });
	const cert = '0f'.repeat(32);
	return {
		s,
		/** Waits for the `n`th request and offers a session that does what `port` says. */
		async offer(n: number, port: number) {
			await until(
				() => got.filter((m) => m === 'media,quic').length >= n,
				5000
			);
			say({ t: 'media-offer', quic: port, token: 'ab'.repeat(32), cert });
		},
		moved: (on: 'quic' | 'ws') => say({ t: 'media', on }),
		on: (where: string) => until(() => media === where, 5000),
		asks: () => got.filter((m) => m === 'media,quic').length,
	};
}

/** A worker that takes pictures and has asked for its media on QUIC once. */
async function viewing() {
	const { json, codec, key, ws, got, worker } = await agreed(
		2,
		LATE_DECODER,
		QUIC
	);
	let media = '';
	worker.addEventListener('message', (e: MessageEvent) => {
		if (e.data.t === 'stats') media = e.data.media;
	});
	const secrets = { token: 'ab'.repeat(32), cert: '0f'.repeat(32) };
	const asks = () => got.filter((m) => m === 'media,quic').length;
	await until(() => asks() === 1, 5000);
	return {
		got,
		acks: () => json().flatMap((m) => (m.t === 'ack' ? m.frame : [])),
		keyRequests: () => json().filter((m) => m.t === 'keyframe').length,
		asks,
		codec,
		key: (frame: number) => key(1, frame),
		offer: (quic: number) =>
			ws.send(JSON.stringify({ t: 'media-offer', quic, ...secrets })),
		moved: (on: string) => ws.send(JSON.stringify({ t: 'media', on })),
		on: (where: string) => until(() => media === where, 5000),
	};
}

/** One that shows frame 9 of epoch 1. */
async function showing() {
	const v = await viewing();
	v.codec(1);
	v.key(9);
	await until(() => v.acks().includes(9), 5000);
	return v;
}

describe('media on QUIC', () => {
	test('after a session that never got ready it asks again on the same socket, and moves', async () => {
		const w = await asking();
		await w.offer(1, QUIC_PORT.neverReady);
		await w.offer(2, QUIC_PORT.ready);
		w.moved('quic');
		await w.on('quic');
		expect(w.asks()).toBe(2);
		expect(w.s.conns.length).toBe(1);
	});

	test('after a session the server ended before any media it asks again', async () => {
		const w = await asking();
		await w.offer(1, QUIC_PORT.refused);
		await w.offer(2, QUIC_PORT.ready);
		w.moved('quic');
		await w.on('quic');
	});

	test('when a session that carried media ends it asks again and moves back', async () => {
		const w = await asking();
		for (const n of [1, 2]) {
			// oxlint-disable-next-line no-await-in-loop
			await w.offer(n, QUIC_PORT.ready);
			w.moved('quic');
			// oxlint-disable-next-line no-await-in-loop
			await w.on('quic');
			w.moved('ws');
			// oxlint-disable-next-line no-await-in-loop
			await w.on('ws');
		}
		await until(() => w.asks() === 3, 5000);
	});

	test('the late end of an earlier session leaves the try in progress alone', async () => {
		const w = await asking();
		await w.offer(1, QUIC_PORT.neverReady);
		await w.offer(2, QUIC_PORT.ready);
		w.moved('ws');
		w.moved('quic');
		await w.on('quic');
		await sleep(200);
		await w.on('quic');
		expect(w.asks()).toBe(2);
	});

	test("a keyframe on QUIC shows before the server's notice, and the socket's older pictures no more", async () => {
		const { acks, asks, key, offer, moved } = await showing();
		offer(QUIC_PORT.neverReady);
		await until(() => asks() === 2, 5000);
		offer(QUIC_PORT.brings);
		await until(() => acks().includes(30), 5000);
		// the end of the first session, and pictures sent before the second took over
		moved('ws');
		key(31);
		moved('quic');
		await sleep(200);
		expect(acks()).toEqual([9, 30]);
		expect(asks()).toBe(2);
		moved('ws');
		key(32);
		await until(() => acks().includes(32), 5000);
		await until(() => asks() === 3, 5000);
	});

	test("a picture on QUIC that goes on from the socket's last shows before the server's notice", async () => {
		const { acks, key, keyRequests, offer, moved, on } = await showing();
		offer(QUIC_PORT.goesOn);
		await on('quic');
		await until(() => acks().includes(10), 5000);
		key(31);
		moved('quic');
		await sleep(200);
		expect(acks()).toEqual([9, 10]);
		// a page that couldn't use the picture would have asked for a keyframe
		expect(keyRequests()).toBe(0);
	});

	test('a picture QUIC left unfinished does not hold up those on the socket after it', async () => {
		const { acks, key, offer, moved, on } = await showing();
		offer(QUIC_PORT.half);
		// it is a keyframe, so it is the switch
		await on('quic');
		moved('quic');
		moved('ws');
		key(31);
		await until(() => acks().includes(31), 5000);
		expect(acks()).toEqual([9, 31]);
	});

	test('nor one whose missing stripe a newer keyframe replaced', async () => {
		const { acks, offer, on } = await showing();
		offer(QUIC_PORT.replaced);
		await on('quic');
		await until(() => acks().includes(31), 5000);
		expect(acks()).toEqual([9, 30, 31]);
	});

	test('nor one that came before its decoders were set up', async () => {
		const { acks, codec, key, offer, moved, on } = await viewing();
		offer(QUIC_PORT.half);
		moved('quic');
		await on('quic');
		await sleep(200);
		moved('ws');
		codec(1);
		key(31);
		await until(() => acks().includes(31), 5000);
		expect(acks()).toEqual([31]);
	});

	test('when the browser finds the session gone it asks for the socket, and later for QUIC', async () => {
		const { acks, asks, got, key, offer, moved } = await showing();
		offer(QUIC_PORT.dies);
		await until(() => acks().includes(30), 5000);
		moved('quic');
		await until(() => got.includes('media,ws'), 5000);
		expect(asks()).toBe(1);
		moved('ws');
		key(31);
		await until(() => acks().includes(31), 5000);
		await until(() => asks() === 2, 5000);
	});

	test("it asks for the socket too when the session is gone before the server's notice of it", async () => {
		const { acks, asks, got, key, offer, moved } = await showing();
		offer(QUIC_PORT.refused);
		await until(() => got.includes('media,ws'), 5000);
		moved('quic');
		moved('ws');
		key(31);
		await until(() => acks().includes(31), 5000);
		await until(() => asks() === 2, 5000);
		expect(got.filter((m) => m === 'media,ws').length).toBe(1);
	});

	test('a server without QUIC is asked once', async () => {
		const w = await asking();
		await until(() => w.asks() === 1, 5000);
		w.s.conns[0].ws!.send(JSON.stringify({ t: 'media-offer' }));
		await sleep(300);
		expect(w.asks()).toBe(1);
	});
});

describe('the production worker', () => {
	test("sends the preamble first, posts open, and posts the server's close with its code and reason", async () => {
		const { s, page, seen } = start({ preamble: () => ['t1', 't2'] });
		page.connect();
		await until(() => (s.conns[0]?.got.length ?? 0) >= 2, 5000);
		expect(s.conns[0].got.slice(0, 2)).toEqual(['t1', 't2']);
		await until(() => seen.status.includes('open'));
		s.conns[0].ws!.close(4401, 'ticket expired');
		await until(() => seen.closes.length === 1);
		expect(seen.closes).toEqual([[4401, 'ticket expired']]);
	});

	test('a server message that is JSON null ends the attempt with PROTOCOL_ERROR', async () => {
		const { s, page, seen } = start({ preamble: () => 'ticket' });
		page.connect();
		await until(() => !!s.conns[0]?.ws && seen.status.includes('open'), 5000);
		s.conns[0].ws!.send('null');
		await until(() => seen.closes.length === 1);
		expect(seen.closes).toEqual([[PROTOCOL_ERROR.code, PROTOCOL_ERROR.reason]]);
		await until(() => s.conns[0].closed);
	});

	test('a malformed video offer ends the attempt with PROTOCOL_ERROR', async () => {
		const { s, page, seen } = start({ preamble: () => 'ticket' });
		page.connect();
		await until(() => !!s.conns[0]?.ws && seen.status.includes('open'), 5000);
		s.conns[0].ws!.send(
			JSON.stringify({
				t: 'hello',
				protocol: 2,
				w: 640,
				h: 360,
				videoOffers: [null],
			})
		);
		await until(() => seen.closes.length === 1, 5000);
		expect(seen.closes).toEqual([[PROTOCOL_ERROR.code, PROTOCOL_ERROR.reason]]);
	});

	test("the page's query flags reach the worker in the fragment of its address", async () => {
		const { s, page, seen } = start({ preamble: () => 'ticket' }, undefined, [
			FLAGGED,
		]);
		page.connect();
		await until(() => !!s.conns[0]?.ws && seen.status.includes('open'), 5000);
		const config = { codec: 'avc1.640028', codedWidth: 640, codedHeight: 360 };
		s.conns[0].ws!.send(
			JSON.stringify({
				t: 'hello',
				protocol: 2,
				w: 640,
				h: 360,
				videoOffers: [{ codec: 'h264', stripes: [{ y: 0, h: 360, config }] }],
			})
		);
		const answer = () => s.conns[0].got.find((m) => m.startsWith('{'));
		await until(() => !!answer(), 5000);
		expect(JSON.parse(answer()!).decode).toEqual([
			{
				...config,
				implementation: 'webcodecs',
				hardwareAcceleration: 'no-preference',
			},
		]);
	});

	test('a negotiation with no common codec closes the socket and reports NO_COMMON_CODEC', async () => {
		const { s, page, seen } = start({ preamble: () => 'ticket' });
		page.connect();
		await until(() => !!s.conns[0]?.ws && seen.status.includes('open'), 5000);
		const ws = s.conns[0].ws!;
		ws.send(
			JSON.stringify({
				t: 'hello',
				protocol: 2,
				w: 640,
				h: 360,
				videoOffers: [],
			})
		);
		ws.send(JSON.stringify({ t: 'codec', epoch: 1, error: 'no-common-codec' }));
		await until(() => seen.closes.length === 1, 5000);
		expect(seen.closes).toEqual([
			[NO_COMMON_CODEC.code, NO_COMMON_CODEC.reason],
		]);
		expect(seen.status.at(-1)).toBe('closed');
		await until(() => s.conns[0].closed);
	});

	test('terminated in the task that posted the preamble reply, it opens no socket', async () => {
		let replied = 0;
		const { s, page } = start({ preamble: () => 'ticket' }, (w) => {
			replied++;
			w.terminate();
		});
		page.connect();
		await until(() => replied === 1, 5000);
		await sleep(1500);
		expect(s.conns.length).toBe(0);
	});

	test("a hello's negotiation that fails after its socket closed leaves the next socket open", async () => {
		const { s, page, seen } = start({ preamble: () => 'ticket' }, undefined, [
			SLOW_DECODER,
		]);
		page.connect();
		await until(() => !!s.conns[0]?.ws && seen.status.includes('open'), 5000);
		const config = { codec: 'avc1.640028', codedWidth: 640, codedHeight: 360 };
		s.conns[0].ws!.send(
			JSON.stringify({
				t: 'hello',
				protocol: 2,
				w: 640,
				h: 360,
				videoOffers: [
					{ codec: 'h264', stripes: [{ y: 0, h: 360, config }] },
					{ codec: 'h264', stripes: '' },
				],
			})
		);
		s.conns[0].ws!.close(4401, 'ticket expired');
		await until(() => seen.closes.length === 1, 5000);
		page.connect();
		await until(() => !!s.conns[1]?.ws && seen.status.includes('open'), 5000);
		await sleep(1000);
		expect(seen.closes).toEqual([[4401, 'ticket expired']]);
		expect(s.conns[1].closed).toBe(false);
	});

	test('shows a keyframe that comes before its decoders are set up', async () => {
		const { json, codec, key } = await agreed(1, LATE_DECODER);
		codec(1);
		key(1);
		expect(json()[0].early).toBe(true);
		await until(() => json().some((m) => m.t === 'ack'), 5000);
		expect(json().slice(1)).toEqual([
			{ t: 'codec-ready', epoch: 1 },
			{ t: 'ack', epoch: 1, frame: 9 },
		]);
	});

	test('drops such a keyframe when the decoders cannot be set up', async () => {
		const { json, codec, key } = await agreed(1, SLOW_DECODER);
		codec(1);
		key(1);
		await until(() => json().length > 1, 5000);
		await sleep(100);
		expect(json().slice(1)).toEqual([
			{ t: 'codec-error', epoch: 1, reason: 'unsupported' },
		]);
	});

	test('keeps a keyframe that comes before the `codec` messages of its epoch and of the one before', async () => {
		const { json, codec, key } = await agreed(1, LATE_DECODER);
		key(2);
		codec(1);
		codec(2);
		await until(() => json().some((m) => m.t === 'ack'), 5000);
		expect(json().slice(1)).toEqual([
			{ t: 'codec-ready', epoch: 2 },
			{ t: 'ack', epoch: 2, frame: 9 },
		]);
	});

	test("keeps the next epoch's keyframe when this one's decoders cannot be set up", async () => {
		const { json, codec, key } = await agreed(1, LATE_DECODER);
		codec(1, 'avc1.f40028');
		key(2);
		await until(() => json().some((m) => m.t === 'codec-error'), 5000);
		codec(2);
		await until(() => json().some((m) => m.t === 'ack'), 5000);
		expect(json().slice(1)).toEqual([
			{ t: 'codec-error', epoch: 1, reason: 'unsupported' },
			{ t: 'codec-ready', epoch: 2 },
			{ t: 'ack', epoch: 2, frame: 9 },
		]);
	});

	for (const [fails, name] of [
		['throws', 'avc1.640028'],
		['reports an error', 'avc1.640029'],
	])
		test(`gives up on a codec whose decoder ${fails} three times`, async () => {
			const { json, codec, key } = await agreed(1, FAILING_DECODER);
			codec(1, name);
			await until(() => json().some((m) => m.t === 'codec-ready'), 5000);
			for (const frame of [9, 10, 11, 12, 13]) key(1, frame);
			await sleep(300);
			expect(json().filter((m) => m.t === 'codec-error')).toEqual([
				{ t: 'codec-error', epoch: 1, reason: 'decode-error' },
			]);
			expect(json().filter((m) => m.t === 'ack')).toEqual([
				{ t: 'ack', epoch: 1, frame: 9 },
				{ t: 'ack', epoch: 1, frame: 10 },
			]);
		});

	test('the hello does not wait for the display rate, which follows once', async () => {
		const { s, page, seen, worker } = start(
			{ preamble: () => 'ticket' },
			undefined,
			[NO_TIMERS]
		);
		page.connect();
		await until(() => !!s.conns[0]?.ws, 5000);
		const json = (c: number) =>
			s.conns[c].got
				.filter((m): m is string => typeof m === 'string' && m[0] === '{')
				.map((m) => JSON.parse(m));
		const offer = JSON.stringify({
			t: 'hello',
			protocol: 2,
			w: 640,
			h: 360,
			videoOffers: [],
		});
		s.conns[0].ws!.send(offer);
		await until(() => s.conns[0].got.includes('v,1'), 4000);
		expect(json(0).length).toBe(1);
		expect(json(0)[0].t).toBe('hello');
		expect(json(0)[0].hz).toBeUndefined();
		worker.postMessage({ t: 'hz', hz: 120 }, []);
		worker.postMessage({ t: 'hz', hz: 120 }, []);
		await until(() => json(0).length === 2, 5000);
		await sleep(100);
		expect(json(0).slice(1)).toEqual([{ t: 'hz', hz: 120 }]);
		s.conns[0].ws!.close(4401, 'ticket expired');
		await until(() => seen.closes.length === 1);
		page.connect();
		await until(() => !!s.conns[1]?.ws, 5000);
		s.conns[1].ws!.send(offer);
		await until(() => json(1).length === 1, 5000);
		await sleep(100);
		expect(json(1).map((m) => [m.t, m.hz])).toEqual([['hello', 120]]);
	});
});
