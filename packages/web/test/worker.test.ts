// The production worker (src/worker.ts) in a real Worker, driven over its lifecycle port by the
// page's PageLife, against a real WebSocket server: the worker's own close and open posts, its
// handling of what the server sends, and termination with a preamble reply in transit.
import { afterEach, describe, expect, test } from 'bun:test';
import { PageLife } from '../src/embed/attempts';
import type { LifeOptions } from '../src/embed/attempts';
import { NO_COMMON_CODEC, PROTOCOL_ERROR } from '../src/embed/types';
import type { Status } from '../src/embed/types';
import { fakeServer, sleep, until } from './server';

const WORKER = new URL('../src/worker.ts', import.meta.url).href;
const PRELOAD = new URL('./worker-preload.ts', import.meta.url).href;
const FLAGGED = new URL('./worker-flagged.ts', import.meta.url).href;
const NO_TIMERS = new URL('./worker-no-timers.ts', import.meta.url).href;
const SLOW_DECODER = new URL('./worker-slow-decoder.ts', import.meta.url).href;
const LATE_DECODER = new URL('./worker-late-decoder.ts', import.meta.url).href;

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

function video(codec: string) {
	const config = { codec, codedWidth: 640, codedHeight: 360 };
	return { codec: 'h264', stripes: [{ y: 0, h: 360, config }] };
}

/** A worker that has answered an H.264 offer: what it sent, and an epoch's `codec` and keyframe. */
async function agreed(decoder: string) {
	const { s, page, seen } = start({ preamble: () => 'ticket' }, undefined, [
		decoder,
	]);
	page.connect();
	await until(() => !!s.conns[0]?.ws && seen.status.includes('open'), 5000);
	const { ws, got } = s.conns[0] as Required<(typeof s.conns)[0]>;
	const json = () => got.filter((m) => m[0] === '{').map((m) => JSON.parse(m));
	const size = { w: 640, h: 360 };
	const codec = (epoch: number, name = 'avc1.640028') =>
		ws.send(JSON.stringify({ t: 'codec', epoch, ...size, ...video(name) }));
	const key = (epoch: number) => {
		const b = new Uint8Array(24);
		b.set([5, 1, 0, 0, 0, 9]);
		b[12] = 1;
		b[19] = epoch;
		ws.send(b);
	};
	const videoOffers = [video('avc1.640028')];
	ws.send(JSON.stringify({ t: 'hello', protocol: 2, ...size, videoOffers }));
	await until(() => json().some((m) => m.t === 'hello'), 5000);
	return { json, codec, key };
}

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
		const { json, codec, key } = await agreed(LATE_DECODER);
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
		const { json, codec, key } = await agreed(SLOW_DECODER);
		codec(1);
		key(1);
		await until(() => json().length > 1, 5000);
		await sleep(100);
		expect(json().slice(1)).toEqual([
			{ t: 'codec-error', epoch: 1, reason: 'unsupported' },
		]);
	});

	test('keeps a keyframe that comes before the `codec` messages of its epoch and of the one before', async () => {
		const { json, codec, key } = await agreed(LATE_DECODER);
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
		const { json, codec, key } = await agreed(LATE_DECODER);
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
