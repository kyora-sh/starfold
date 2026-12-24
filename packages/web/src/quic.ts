// A viewer's video and audio on QUIC, through WebTransport, beside the WebSocket that keeps
// everything else. The server offers it with the port, a one-time token and the SHA-256 of
// its self-signed certificate; the session pins that hash, sends the token on its first
// stream, and from then on takes the streams the server opens. Anything that goes wrong
// before the token is sent, or a session not ready within QUIC_WAIT_MS, and it is closed:
// the media never left the WebSocket, so nothing stalls. The worker asks again after a pause
// (QuicPauses), also when a session that carried media ends.
//
// Each video message comes on a stream of its own that ends with a 4-byte count of the
// messages of its stripe sent before it; audio comes on one stream that starts with
// Bin.Audio and carries each message after a 4-byte length.

import { Bin, VIDEO_V2_HEADER_BYTES } from './protocol';

export interface QuicOffer {
	quic: number;
	token: string;
	cert: string;
	input?: number;
}

/**
 * How long a session may take to be ready. The media is on the WebSocket meanwhile, and on a
 * link that loses packets a handshake can take seconds. Chrome gives up by itself after 4 s
 * without an answer, and the server 5 s after the first packet it took if it has no token yet.
 */
export const QUIC_WAIT_MS = 8000;

/** The pause after the first try that failed, and the longest one. */
export const QUIC_PAUSE_MS = 1000;
export const QUIC_MAX_PAUSE_MS = 300_000;
/** A session that carried media this long makes the next pause the first one again. */
export const QUIC_STEADY_MS = 60_000;

/**
 * The pauses between tries. Each is twice the one before, so where UDP never gets through a
 * session tries about 20 times in its first hour and 12 times in each one after.
 */
export class QuicPauses {
	private pause = QUIC_PAUSE_MS;

	/** The pause after a try that failed, or a session that carried media for `carriedMs`. */
	next(carriedMs = 0): number {
		if (carriedMs >= QUIC_STEADY_MS) this.pause = QUIC_PAUSE_MS;
		const p = this.pause;
		this.pause = Math.min(2 * p, QUIC_MAX_PAUSE_MS);
		return p;
	}
}

type WebTransportClass = typeof WebTransport;

/**
 * Whether `WT` can pin a certificate hash: it reads `serverCertificateHashes` when it
 * converts its options, which happens before the URL is checked, so the `data:` URL makes
 * it throw without connecting anywhere.
 */
export function canPin(
	WT: unknown = (globalThis as { WebTransport?: unknown }).WebTransport
): boolean {
	if (typeof WT !== 'function') return false;
	let read = false;
	const options = {
		get serverCertificateHashes() {
			read = true;
			return undefined;
		},
	};
	try {
		(new (WT as WebTransportClass)('data:,', options) as WebTransport).close();
	} catch {}
	return read;
}

function bytesOfHex(h: string): Uint8Array<ArrayBuffer> {
	const b = new Uint8Array(h.length / 2);
	for (let i = 0; i < b.length; i++)
		b[i] = parseInt(h.slice(2 * i, 2 * i + 2), 16);
	return b;
}

/** Whether count `a` comes before `c`, modulo 2^32. */
const before = (a: number, c: number) => ((a - c) | 0) < 0;

/**
 * Puts a session's video back in each stripe's order: a message waits for those of its
 * stripe sent before it, and a keyframe goes at once and drops what it replaces.
 */
export class StripeOrder {
	private next = new Map<number, number>();
	private held = new Map<number, Map<number, Uint8Array>>();

	constructor(private readonly out: (m: Uint8Array) => void) {}

	/** A video stream read to its end. */
	take(b: Uint8Array) {
		if (b.length < VIDEO_V2_HEADER_BYTES + 4) return;
		const m = b.subarray(0, b.length - 4);
		const n = new DataView(b.buffer, b.byteOffset + m.length, 4).getUint32(0);
		const stripe = m[10];
		const next = this.next.get(stripe) ?? 0;
		if (before(n, next)) return;
		let held = this.held.get(stripe);
		if (!held) this.held.set(stripe, (held = new Map()));
		if (n !== next && (m[1] & 1) === 0) {
			held.set(n, m);
			return;
		}
		for (const k of held.keys()) if (before(k, n)) held.delete(k);
		this.out(m);
		let k = (n + 1) >>> 0;
		for (let h = held.get(k); h; h = held.get(k)) {
			held.delete(k);
			this.out(h);
			k = (k + 1) >>> 0;
		}
		this.next.set(stripe, k);
	}
}

export class QuicMedia {
	private wt: WebTransport | null = null;

	/** `ended` is called when a session that `open` said true to ends, unless `close` ended it. */
	constructor(
		private readonly WT: WebTransportClass,
		private readonly ended: () => void = () => {}
	) {}

	/**
	 * Opens the session to `host` and sends the token. False, with the session closed, on any
	 * error or after `waitMs`; then `message` is never called.
	 */
	async open(
		host: string,
		o: QuicOffer,
		message: (m: Uint8Array) => void,
		waitMs = QUIC_WAIT_MS
	): Promise<boolean> {
		this.close();
		let wt: WebTransport;
		try {
			wt = new this.WT(`https://${host}:${o.quic}/media`, {
				serverCertificateHashes: [
					{ algorithm: 'sha-256', value: bytesOfHex(o.cert) },
				],
			});
		} catch {
			return false;
		}
		this.wt = wt;
		wt.closed.catch(() => {});
		let timer: ReturnType<typeof setTimeout> | undefined;
		const late = new Promise<boolean>((r) => {
			timer = setTimeout(() => r(false), waitMs);
		});
		const sent = (async () => {
			await wt.ready;
			const w = (await wt.createUnidirectionalStream()).getWriter();
			await w.write(new TextEncoder().encode(o.token));
			// resolves only once the server has acknowledged it, which may be after its first media
			w.close().catch(() => {});
			return true;
		})().catch(() => false);
		const ok = await Promise.race([sent, late]);
		clearTimeout(timer);
		if (this.wt !== wt) {
			try {
				wt.close();
			} catch {}
			return false;
		}
		if (!ok) {
			this.close();
			return false;
		}
		const order = new StripeOrder((m) => this.wt === wt && message(m));
		void this.streams(wt, order, message);
		void this.copies(wt, order);
		const ended = () => this.wt === wt && this.ended();
		wt.closed.then(ended, ended);
		return true;
	}

	/**
	 * What sends a string in a datagram, which may be lost, or null without a way to. Safari
	 * has only `createWritable`, Chrome before 159 and Firefox before 155 only `writable`.
	 */
	datagrams(): ((s: string) => void) | null {
		const d = this.wt?.datagrams as
			| {
					createWritable?: () => WritableStream<Uint8Array>;
					writable?: WritableStream<Uint8Array>;
			  }
			| undefined;
		try {
			const w = (d?.createWritable?.() ?? d?.writable)?.getWriter();
			if (!w) return null;
			return (s) => void w.write(new TextEncoder().encode(s)).catch(() => {});
		} catch {
			return null;
		}
	}

	close() {
		const wt = this.wt;
		this.wt = null;
		try {
			wt?.close();
		} catch {}
	}

	/** Pictures that come in a datagram too: whichever comes first counts. */
	private async copies(wt: WebTransport, order: StripeOrder) {
		try {
			const r = wt.datagrams.readable.getReader();
			for (;;) {
				// oxlint-disable-next-line no-await-in-loop
				const { value, done } = await r.read();
				if (done || this.wt !== wt) return;
				order.take(value);
			}
		} catch {}
	}

	private async streams(
		wt: WebTransport,
		order: StripeOrder,
		message: (m: Uint8Array) => void
	) {
		const r = wt.incomingUnidirectionalStreams.getReader();
		try {
			for (;;) {
				// oxlint-disable-next-line no-await-in-loop
				const { value, done } = await r.read();
				if (done || this.wt !== wt) return;
				void this.stream(value, order, (m) => this.wt === wt && message(m));
			}
		} catch {}
	}

	/** One stream: audio as each message completes, video once the stream ends. */
	private async stream(
		s: ReadableStream<Uint8Array>,
		order: StripeOrder,
		audio: (m: Uint8Array) => void
	) {
		const r = s.getReader();
		const parts: Uint8Array[] = [];
		let size = 0;
		let isAudio: boolean | null = null;
		let buf = new Uint8Array(0);
		try {
			for (;;) {
				// oxlint-disable-next-line no-await-in-loop
				const { value, done } = await r.read();
				if (done) break;
				let chunk = value;
				if (isAudio === null) {
					isAudio = chunk[0] === Bin.Audio;
					if (isAudio) chunk = chunk.subarray(1);
				}
				if (!isAudio) {
					parts.push(chunk);
					size += chunk.length;
					continue;
				}
				const more = new Uint8Array(buf.length + chunk.length);
				more.set(buf);
				more.set(chunk, buf.length);
				buf = more;
				let at = 0;
				while (buf.length >= at + 4) {
					const n = new DataView(buf.buffer, buf.byteOffset + at, 4).getUint32(
						0
					);
					if (buf.length < at + 4 + n) break;
					audio(buf.slice(at + 4, at + 4 + n));
					at += 4 + n;
				}
				buf = buf.slice(at);
			}
		} catch {
			return;
		}
		if (isAudio) return;
		const m = new Uint8Array(size);
		let at = 0;
		for (const p of parts) {
			m.set(p, at);
			at += p.length;
		}
		order.take(m);
	}
}
