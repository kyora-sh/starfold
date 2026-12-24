import { describe, expect, test } from 'bun:test';
import { Bin, VIDEO_V2_HEADER_BYTES } from '../src/protocol';
import {
	canPin,
	QUIC_MAX_PAUSE_MS,
	QUIC_PAUSE_MS,
	QUIC_STEADY_MS,
	QUIC_WAIT_MS,
	QuicMedia,
	QuicPauses,
	StripeOrder,
} from '../src/quic';
import { until } from './server';

/** A video stream's bytes: a protocol 2 message of `stripe`, then its stripe's count `n`. */
function stream(
	stripe: number,
	frame: number,
	key: boolean,
	n: number
): Uint8Array {
	const b = new Uint8Array(VIDEO_V2_HEADER_BYTES + 3 + 4);
	const v = new DataView(b.buffer);
	b[0] = Bin.VideoV2;
	b[1] = key ? 1 : 0;
	v.setUint32(2, frame);
	b[10] = stripe;
	v.setUint32(b.length - 4, n);
	return b;
}

const frameOf = (m: Uint8Array) =>
	new DataView(m.buffer, m.byteOffset).getUint32(2);

describe('StripeOrder', () => {
	test('a message waits for those of its stripe sent before it, other stripes do not', () => {
		const out: number[] = [];
		const o = new StripeOrder((m) => out.push(m[10] * 100 + frameOf(m)));
		o.take(stream(0, 2, false, 1));
		o.take(stream(1, 2, false, 0));
		expect(out).toEqual([102]);
		o.take(stream(0, 1, true, 0));
		expect(out).toEqual([102, 1, 2]);
		o.take(stream(0, 1, true, 0));
		expect(out).toEqual([102, 1, 2]);
	});

	test('a keyframe goes at once and drops what it replaces', () => {
		const out: number[] = [];
		const o = new StripeOrder((m) => out.push(frameOf(m)));
		o.take(stream(0, 1, true, 0));
		o.take(stream(0, 3, false, 2));
		o.take(stream(0, 5, false, 4));
		o.take(stream(0, 4, true, 3));
		expect(out).toEqual([1, 4, 5]);
		o.take(stream(0, 2, false, 1));
		expect(out).toEqual([1, 4, 5]);
	});

	test('the count wraps around without stalling the stripe', () => {
		const out: number[] = [];
		const o = new StripeOrder((m) => out.push(frameOf(m)));
		o.take(stream(0, 1, true, 0x40000000));
		o.take(stream(0, 2, true, 0x80000000));
		o.take(stream(0, 3, true, 0xc0000000));
		o.take(stream(0, 4, true, 0xfffffffe));
		o.take(stream(0, 6, false, 0));
		o.take(stream(0, 5, false, 0xffffffff));
		o.take(stream(0, 7, false, 1));
		o.take(stream(0, 9, false, 0xfffffff0));
		expect(out).toEqual([1, 2, 3, 4, 5, 6, 7]);
	});
});

const strict = (url: string) => {
	if (!url.startsWith('https:')) throw new SyntaxError(url);
};

describe('canPin', () => {
	test('only a WebTransport that reads serverCertificateHashes, and it connects nowhere', () => {
		const made: string[] = [];
		class Pins {
			constructor(url: string, o?: { serverCertificateHashes?: unknown }) {
				void o?.serverCertificateHashes;
				strict(url);
				made.push(url);
			}
			close() {}
		}
		class Older {
			constructor(url: string) {
				strict(url);
				made.push(url);
			}
			close() {}
		}
		expect(canPin(undefined)).toBe(false);
		expect(canPin(Pins)).toBe(true);
		expect(canPin(Older)).toBe(false);
		expect(made).toEqual([]);
	});
});

type Options = {
	serverCertificateHashes: { algorithm: string; value: Uint8Array }[];
};

/** A WebTransport whose `ready` is what `ready()` gives. */
function fakeTransport(ready: () => Promise<void>) {
	class Fake {
		static made: Fake[] = [];
		ready = ready();
		end!: () => void;
		closed = new Promise<void>((r) => (this.end = r));
		closes = 0;
		token = '';
		push!: (s: ReadableStream<Uint8Array>) => void;
		incomingUnidirectionalStreams = new ReadableStream<
			ReadableStream<Uint8Array>
		>({
			start: (c) => {
				this.push = (s) => c.enqueue(s);
			},
		});
		constructor(
			public url: string,
			public options: Options
		) {
			Fake.made.push(this);
		}
		async createUnidirectionalStream() {
			return new WritableStream<Uint8Array>({
				write: (b) => {
					this.token += new TextDecoder().decode(b);
				},
			});
		}
		close() {
			this.closes++;
		}
	}
	return Fake;
}

const chunks = (...parts: number[][]) =>
	new ReadableStream<Uint8Array>({
		start(c) {
			for (const p of parts) c.enqueue(new Uint8Array(p));
			c.close();
		},
	});

const offer = (cert: string) => ({ quic: 7000, token: 'ab'.repeat(32), cert });
const CERT_A = '0f'.repeat(32);
const CERT_B = 'e1'.repeat(32);
const settle = () => new Promise((r) => setTimeout(r, 50));

describe('QuicPauses', () => {
	test('each pause is twice the one before, up to the longest', () => {
		const p = new QuicPauses();
		const got = Array.from({ length: 11 }, () => p.next());
		expect(got[0]).toBe(QUIC_PAUSE_MS);
		expect(got[1]).toBe(2 * QUIC_PAUSE_MS);
		expect(got.slice(-2)).toEqual([QUIC_MAX_PAUSE_MS, QUIC_MAX_PAUSE_MS]);
	});

	test('a try costs next to nothing where UDP never gets through', () => {
		const p = new QuicPauses();
		let tries = 0;
		for (let t = 0; t < 3_600_000; t += QUIC_WAIT_MS + p.next()) tries++;
		expect(tries).toBe(19);
	});

	test('a session that carried media for a while starts them over, a short one does not', () => {
		const p = new QuicPauses();
		p.next();
		expect(p.next(QUIC_STEADY_MS - 1)).toBe(2 * QUIC_PAUSE_MS);
		expect(p.next(QUIC_STEADY_MS)).toBe(QUIC_PAUSE_MS);
	});
});

describe('QuicMedia', () => {
	test('it says when a session ends, unless it closed it itself', async () => {
		const Fake = fakeTransport(() => Promise.resolve());
		let ended = 0;
		const q = new QuicMedia(Fake as unknown as typeof WebTransport, () => {
			ended++;
		});
		expect(await q.open('127.0.0.1', offer(CERT_A), () => {})).toBe(true);
		q.close();
		Fake.made[0].end();
		await settle();
		expect(ended).toBe(0);
		expect(await q.open('127.0.0.1', offer(CERT_A), () => {})).toBe(true);
		Fake.made[1].end();
		await until(() => ended === 1);
	});

	test('datagrams go out in whichever way the browser has, and it says when it has none', async () => {
		const Fake = fakeTransport(() => Promise.resolve());
		const q = new QuicMedia(Fake as unknown as typeof WebTransport);
		expect(q.datagrams()).toBeNull();
		const got: string[] = [];
		const sink = () =>
			new WritableStream<Uint8Array>({
				write: (b) => void got.push(new TextDecoder().decode(b)),
			});
		for (const [way, sends] of [
			[{ writable: sink() }, true],
			[{ createWritable: sink }, true],
			[{}, false],
			[undefined, false],
		] as const) {
			// oxlint-disable-next-line no-await-in-loop
			await q.open('127.0.0.1', offer(CERT_A), () => {});
			Object.assign(Fake.made.at(-1)!, { datagrams: way });
			const send = q.datagrams();
			expect(send !== null).toBe(sends);
			send?.('n,2,k,97,1');
		}
		await until(() => got.length === 2);
		expect(got).toEqual(['n,2,k,97,1', 'n,2,k,97,1']);
		q.close();
	});

	test('a session is ready before the server has acknowledged the token', async () => {
		const Fake = fakeTransport(() => Promise.resolve());
		Fake.prototype.createUnidirectionalStream = async () =>
			new WritableStream({ close: () => new Promise<void>(() => {}) });
		const q = new QuicMedia(Fake as unknown as typeof WebTransport);
		expect(await q.open('127.0.0.1', offer(CERT_A), () => {}, 300)).toBe(true);
		q.close();
	});

	test('a ready session pins the offered hash, sends the token, and takes video and audio', async () => {
		const Fake = fakeTransport(() => Promise.resolve());
		const got: number[][] = [];
		const q = new QuicMedia(Fake as unknown as typeof WebTransport);
		expect(
			await q.open('127.0.0.1', offer(CERT_A), (m) => got.push([...m]))
		).toBe(true);
		const wt = Fake.made[0];
		expect(wt.url).toBe('https://127.0.0.1:7000/media');
		expect(wt.options.serverCertificateHashes[0].algorithm).toBe('sha-256');
		expect([...wt.options.serverCertificateHashes[0].value]).toEqual(
			Array(32).fill(0x0f)
		);
		expect(wt.token).toBe('ab'.repeat(32));
		wt.push(chunks([...stream(0, 2, false, 1)]));
		wt.push(
			chunks(
				[Bin.Audio, 0, 0, 0, 3, Bin.Audio, 9],
				[9, 0, 0, 0, 2, Bin.Audio, 8]
			)
		);
		await until(() => got.length >= 2);
		expect(got).toEqual([
			[Bin.Audio, 9, 9],
			[Bin.Audio, 8],
		]);
		const first = stream(0, 1, true, 0);
		wt.push(chunks([...first.subarray(0, 5)], [...first.subarray(5)]));
		await until(() => got.length >= 4);
		expect(got.slice(2).map((m) => frameOf(new Uint8Array(m)))).toEqual([1, 2]);
		q.close();
		wt.push(chunks([...stream(0, 3, false, 2)]));
		await settle();
		expect(got.length).toBe(4);
	});

	test('a picture that also comes in a datagram counts once, whichever comes first', async () => {
		const Fake = fakeTransport(() => Promise.resolve());
		let copy!: (b: Uint8Array) => void;
		const readable = new ReadableStream<Uint8Array>({
			start: (c) => {
				copy = (b) => c.enqueue(b);
			},
		});
		Object.assign(Fake.prototype, { datagrams: { readable } });
		const got: number[] = [];
		const q = new QuicMedia(Fake as unknown as typeof WebTransport);
		await q.open('127.0.0.1', offer(CERT_A), (m) => got.push(frameOf(m)));
		const wt = Fake.made[0];
		copy(stream(0, 1, true, 0));
		await until(() => got.length === 1);
		copy(new Uint8Array(0));
		copy(stream(0, 3, false, 2));
		wt.push(chunks([...stream(0, 1, true, 0)]));
		wt.push(chunks([...stream(0, 2, false, 1)]));
		await until(() => got.length === 3);
		copy(stream(0, 2, false, 1));
		wt.push(chunks([...stream(0, 3, false, 2)]));
		wt.push(chunks([...stream(0, 4, false, 3)]));
		await until(() => got.length === 4);
		await settle();
		expect(got).toEqual([1, 2, 3, 4]);
		q.close();
	});

	test('with UDP blocked it gives up after the wait and closes the session', async () => {
		const Fake = fakeTransport(() => new Promise<void>(() => {}));
		const t0 = performance.now();
		const ok = await new QuicMedia(Fake as unknown as typeof WebTransport).open(
			'127.0.0.1',
			offer(CERT_A),
			() => {},
			300
		);
		const took = performance.now() - t0;
		expect(ok).toBe(false);
		expect(took).toBeGreaterThanOrEqual(295);
		expect(took).toBeLessThan(1300);
		expect(Fake.made[0].closes).toBe(1);
	});

	test('a certificate that is not the hash ends the try at once', async () => {
		const Fake = fakeTransport(() => Promise.reject(new Error('certificate')));
		const t0 = performance.now();
		const ok = await new QuicMedia(Fake as unknown as typeof WebTransport).open(
			'127.0.0.1',
			offer(CERT_A),
			() => {}
		);
		expect(ok).toBe(false);
		expect(performance.now() - t0).toBeLessThan(QUIC_WAIT_MS / 3);
		expect(Fake.made[0].closes).toBe(1);
		expect(Fake.made[0].token).toBe('');
	});

	test('after the certificate rolls, the next offer pins the new hash', async () => {
		const Fake = fakeTransport(() => Promise.resolve());
		for (const cert of [CERT_A, CERT_B]) {
			const q = new QuicMedia(Fake as unknown as typeof WebTransport);
			// oxlint-disable-next-line no-await-in-loop
			expect(await q.open('127.0.0.1', offer(cert), () => {})).toBe(true);
			q.close();
		}
		const pinned = Fake.made.map(
			(w) => w.options.serverCertificateHashes[0].value[0]
		);
		expect(pinned).toEqual([0x0f, 0xe1]);
	});

	test('a second open leaves the first closed and keeps its own session', async () => {
		let n = 0;
		const Fake = fakeTransport(() =>
			n++ === 0 ? new Promise<void>(() => {}) : Promise.resolve()
		);
		const q = new QuicMedia(Fake as unknown as typeof WebTransport);
		const first = q.open('127.0.0.1', offer(CERT_A), () => {}, 50);
		expect(await q.open('127.0.0.1', offer(CERT_B), () => {})).toBe(true);
		expect(await first).toBe(false);
		expect(Fake.made[0].closes).toBeGreaterThan(0);
		expect(Fake.made[1].closes).toBe(0);
	});

	test('a reset video stream is dropped and the keyframe after it goes through', async () => {
		const Fake = fakeTransport(() => Promise.resolve());
		const got: number[] = [];
		const q = new QuicMedia(Fake as unknown as typeof WebTransport);
		await q.open('127.0.0.1', offer(CERT_A), (m) => got.push(frameOf(m)));
		const wt = Fake.made[0];
		wt.push(
			new ReadableStream<Uint8Array>({
				start(c) {
					c.enqueue(stream(0, 1, false, 0).subarray(0, 4));
					c.error(new Error('reset'));
				},
			})
		);
		wt.push(chunks([...stream(0, 2, false, 1)]));
		wt.push(chunks([...stream(0, 3, true, 2)]));
		await until(() => got.length >= 1);
		await settle();
		expect(got).toEqual([3]);
		q.close();
	});
});
