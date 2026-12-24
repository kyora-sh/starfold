// Loaded after worker-preload.ts for the tests of media on QUIC: timers of a second and more
// run 100 times as fast, and a WebTransport that pins certificates, whose sessions do what the
// offered port says (server.ts, QUIC_PORT).
import { keyframe, QUIC_PORT } from './server';

const fast =
	(set: (f: () => void, ms: number) => unknown) =>
	(f: () => void, ms = 0) =>
		set(f, ms >= 1000 ? ms / 100 : ms);

/** A video stream: a keyframe and the count of its stripe's messages before it. */
const oneKeyframe = (parts: number) =>
	new ReadableStream({
		start(c) {
			c.enqueue(keyframe(1, 30, parts));
			c.enqueue(new Uint8Array(4));
			c.close();
		},
	});

class FakeTransport {
	ready: Promise<void>;
	closed: Promise<void>;
	private streams!: ReadableStreamDefaultController<ReadableStream>;
	incomingUnidirectionalStreams = new ReadableStream<ReadableStream>({
		start: (c) => {
			this.streams = c;
		},
	});
	private end!: () => void;
	private readonly port: number;

	constructor(url: string, o: { serverCertificateHashes?: unknown }) {
		void o.serverCertificateHashes;
		if (!url.startsWith('https:')) throw new SyntaxError(url);
		this.port = +new URL(url).port;
		this.closed = new Promise((r) => (this.end = r));
		this.ready =
			this.port === QUIC_PORT.neverReady
				? new Promise(() => {})
				: Promise.resolve();
	}
	async createUnidirectionalStream() {
		return new WritableStream({
			close: () => {
				if (this.port === QUIC_PORT.refused) this.end();
				if ([QUIC_PORT.brings, QUIC_PORT.dies].includes(this.port))
					this.streams.enqueue(oneKeyframe(1));
				if (this.port === QUIC_PORT.dies) setTimeout(() => this.end(), 100);
				if (this.port === QUIC_PORT.half) this.streams.enqueue(oneKeyframe(2));
			},
		});
	}
	close() {
		this.end();
	}
}

Object.assign(globalThis, {
	setTimeout: fast(setTimeout),
	setInterval: fast(setInterval),
	WebTransport: FakeTransport,
});
