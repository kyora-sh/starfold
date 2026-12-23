// Loaded after worker-preload.ts for the tests in which pictures come before the decoders are
// set up: every configuration check answers after LATE_MS, "supported" but for High 4:4:4, and
// each chunk decodes to a picture at once.
const LATE_MS = 200;
class LateDecoder {
	static isConfigSupported = ({ codec }: { codec: string }) =>
		new Promise((r) =>
			setTimeout(() => r({ supported: !codec.startsWith('avc1.f4') }), LATE_MS)
		);
	state = 'configured';
	constructor(private readonly sink: { output(f: unknown): void }) {}
	configure() {}
	decode({ timestamp }: { timestamp: number }) {
		const size = { displayWidth: 640, displayHeight: 360 };
		queueMicrotask(() => this.sink.output({ timestamp, ...size, close() {} }));
	}
	close() {
		this.state = 'closed';
	}
}
class Chunk {
	timestamp: number;
	constructor(init: { timestamp: number }) {
		this.timestamp = init.timestamp;
	}
}
Object.assign(globalThis, {
	VideoDecoder: LateDecoder,
	EncodedVideoChunk: Chunk,
});
