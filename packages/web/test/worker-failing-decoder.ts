// loaded after worker-preload.ts for the tests in which every picture fails to decode: with
// THROWS as the codec decode() throws, with any other the decoder reports an error.
const THROWS = 'avc1.640028';
class FailingDecoder {
	static isConfigSupported = async () => ({ supported: true });
	state = 'configured';
	private codec = '';
	constructor(private readonly sink: { error(e: Error): void }) {}
	configure({ codec }: { codec: string }) {
		this.codec = codec;
	}
	decode() {
		if (this.codec === THROWS) throw new Error('no');
		queueMicrotask(() => {
			this.state = 'closed';
			this.sink.error(new Error('no'));
		});
	}
	close() {
		this.state = 'closed';
	}
}
Object.assign(globalThis, {
	VideoDecoder: FailingDecoder,
	EncodedVideoChunk: Object,
});
